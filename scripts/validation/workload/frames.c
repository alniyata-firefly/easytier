#include <errno.h>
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
static uint64_t now(void){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return (uint64_t)t.tv_sec*1000000000ULL+(uint64_t)t.tv_nsec;}
static unsigned parts(unsigned i,int v){return v?(i%30?5u:25u):(i%20?2u:16u);}
static void fill_payload(unsigned i,unsigned j,unsigned char *out,size_t len){
    uint32_t x=42u^(i*2654435761u)^(j*2246822519u);
    for(size_t k=0;k<len;k++){x=x*1664525u+1013904223u;out[k]=(unsigned char)(x>>24);}
}
int main(int argc,char**argv){
if(argc<3)return 1;
int rx=*argv[1]=='r',v=*argv[2]=='v',s=socket(AF_INET6,SOCK_DGRAM,0);
if(s<0)return 1;
struct sockaddr_in6 a={.sin6_family=AF_INET6,.sin6_port=htons((uint16_t)(8550+v))};
inet_pton(AF_INET6,"fd77::2",&a.sin6_addr);
Frame f;unsigned char expected[sizeof f.payload];unsigned seen[N]={0};
int got=0,fast=0,good=0,full=0,total=0,pkts=0;
for(unsigned i=0;i<N;i++)total+=(int)parts(i,v);
if(rx){
 if(bind(s,(void*)&a,sizeof a))return 1;
 struct timeval t={1,0};setsockopt(s,SOL_SOCKET,SO_RCVTIMEO,&t,sizeof t);
 while(pkts<total){
  ssize_t r=recv(s,&f,sizeof f,0);
  if(r<0){if(errno==EAGAIN||errno==EWOULDBLOCK)break;return 4;}
  if((size_t)r!=sizeof f)return 4;
  unsigned i=f.id,p=parts(i,v);
  if(i>=N||f.part>=p)return 2;
  fill_payload(i,f.part,expected,sizeof expected);
  if(memcmp(f.payload,expected,sizeof expected)!=0)return 5;
  unsigned bit=1u<<f.part;if(seen[i]&bit)continue;seen[i]|=bit;pkts++;
  if(seen[i]==(1u<<p)-1u){uint64_t dt=now()-f.t;full++;fast+=dt<=16666667ULL;good+=dt<=50000000ULL;got+=dt<=100000000ULL;}
 }
 printf("FRAME %s %d %d %d %d %d %d %d\n",argv[2],total,pkts,N,full,fast,good,got);
}else{
 uint64_t start=now();
 for(unsigned i=0;i<N;i++){
  uint64_t t=start+(uint64_t)i*1000000000ULL/60ULL;
  struct timespec ts={(time_t)(t/1000000000ULL),(long)(t%1000000000ULL)};
  clock_nanosleep(CLOCK_MONOTONIC,TIMER_ABSTIME,&ts,NULL);
  f.t=now();f.id=i;
  for(unsigned j=0;j<parts(i,v);j++){
   f.part=j;fill_payload(i,j,f.payload,sizeof f.payload);
   if(sendto(s,&f,sizeof f,0,(void*)&a,sizeof a)!=(ssize_t)sizeof f)return 3;
  }
 }
}
return 0;}
