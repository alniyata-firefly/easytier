#include <arpa/inet.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <time.h>
#include <sys/time.h>
#define CHECK(x) if((x)<0){perror(#x);return 1;}
double now(){struct timespec t;clock_gettime(CLOCK_MONOTONIC,&t);return t.tv_sec+t.tv_nsec*1e-9;}
char buf[1200],ref[1200],seen[10000];
void fill(char *p,int i){
 unsigned x=i+785;
 memcpy(p,&i,4);
 for(int j=4;j<1200;j++){x=x*1664525+1013904223;p[j]=(i%2||j<300)?x>>24:65;}
}
int main(int argc,char**v){
 int rx=*v[1]=='r',udp=*v[2]=='u',v6=strchr(v[3],':')!=NULL;
 int af=v6?AF_INET6:AF_INET,s=socket(af,udp?SOCK_DGRAM:SOCK_STREAM,0);
 struct sockaddr_in6 a={.sin6_family=af,.sin6_port=htons(udp?9876:9877)};
 inet_pton(af,v[3],v6?(void*)&a.sin6_addr:(void*)&((struct sockaddr_in*)&a)->sin_addr);
 int len=v6?sizeof a:sizeof(struct sockaddr_in),n=udp?(getenv("LONG_RUN")?10000:1500):1000;
 if(rx){
 int one=1;setsockopt(s,SOL_SOCKET,SO_REUSEADDR,&one,sizeof one);
 CHECK(bind(s,(void*)&a,len));
 if(!udp){CHECK(listen(s,1));CHECK(s=accept(s,NULL,NULL));}
 struct timeval t={1,0};setsockopt(s,SOL_SOCKET,SO_RCVTIMEO,&t,sizeof t);
 }else{CHECK(connect(s,(void*)&a,len));}
 double start=now();int count=0,bad=0,dup=0;
 for(int j=0;j<n;){
 if(rx){
 int k=recv(s,buf,sizeof buf,MSG_WAITALL);
 if(k<=0)break;
 int i;memcpy(&i,buf,4);
 if(k!=1200||i<0||i>=n){bad++;continue;}
 fill(ref,i);
 if(memcmp(buf,ref,1200)||(!udp&&i!=j))bad++;
 else if(seen[i]++)dup++;else count++;
 if(!udp||count==n)j=udp?n:j+1;
 }else{
 fill(buf,j++); if(send(s,buf,1200,0)!=1200)return 2;
 if(udp)usleep(3000);
 }}
 if(rx){printf("CHECK %s total=%d ok=%d bad=%d dup=%d\n",v[2],n,count,bad,dup);if(!udp)write(s,"K",1);}
 else{if(!udp&&read(s,buf,1)!=1)return 3;printf("SEND %s seconds=%.3f Mbps=%.3f\n",v[2],now()-start,n*.0096/(now()-start));}
 return bad||(!udp&&rx&&count!=n);
}
