#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>
#include <arpa/inet.h>
#include <time.h>
#include <unistd.h>
#include <sys/time.h>
#define N 180
typedef struct {uint64_t t;unsigned id,part;unsigned char payload[1184];} Frame;
uint64_t now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return (uint64_t)t.tv_sec*1000000000+t.tv_nsec;}
int parts(int i,int v){return v?(i%30?5:25):(i%20?2:16);}
int main(int argc,char**argv){
int rx=*argv[1]=='r',v=*argv[2]=='v',s=socket(AF_INET6,SOCK_DGRAM,0);struct sockaddr_in6 a={.sin6_family=AF_INET6,.sin6_port=htons(8550+v)};inet_pton(AF_INET6,"fd77::2",&a.sin6_addr);
Frame f;unsigned seen[N]={0};int got=0,fast=0,good=0,full=0,total=0,pkts=0;
for(int i=0;i<N;i++)total+=parts(i,v);
if(rx){
 if(bind(s,(void*)&a,sizeof a))return 1;
 struct timeval t={1,0};setsockopt(s,SOL_SOCKET,SO_RCVTIMEO,&t,sizeof t);
 while(pkts<total&&recv(s,&f,sizeof f,0)==sizeof f){int i=f.id;if(i>=N||f.part>=parts(i,v))return 2;
 unsigned bit=1u<<f.part;if(seen[i]&bit)continue;seen[i]|=bit;pkts++;
 if(seen[i]==(1u<<parts(i,v))-1){uint64_t dt=now()-f.t;full++;fast+=dt<=16666667;good+=dt<=50000000;got+=dt<=100000000;}}
 printf("FRAME %s %d %d %d %d %d %d %d\n",argv[2],total,pkts,N,full,fast,good,got);
}else{
uint64_t start=now();unsigned x=42;
for(int i=0;i<N;i++){uint64_t t=start+i*1000000000ULL/60;struct timespec ts={t/1000000000,t%1000000000};clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&ts,NULL);
f.t=now();f.id=i;
for(int j=0;j<parts(i,v);j++){f.part=j;for(int k=0;k<sizeof f.payload;k++){x=x*1664525+1013904223;f.payload[k]=x>>24;}
if(sendto(s,&f,sizeof f,0,(void*)&a,sizeof a)!=sizeof f)return 3;}}}return 0;}
